use std::sync::Mutex;

use providers::ContentBlock;

use super::*;
use crate::source::tests::Recorded;
use crate::test_support::{ScriptedModel, Step, decision, text, tool};

mod prompts;

#[tokio::test]
async fn only_production_replay_with_a_host_budget_gets_cpu_placement() {
    let fixture = Fixture::new().await;
    let mut deps = fixture.deps(vec![], vec![]);
    let root = fixture.user.path();
    deps.isolation = Isolation::Production;
    assert!(deps.replay_cpu_placement(root).is_none());
    deps.shell_cpu_budget = Some(Arc::new(sandbox::ShellCpuBudget::new(
        &"a".repeat(64),
        std::num::NonZeroU32::new(1),
        Arc::new(|_| None),
        sandbox::SpawnLedger::new(),
    )));
    assert!(deps.replay_cpu_placement(root).is_some());
    deps.isolation = Isolation::DirectUnchecked;
    assert!(deps.replay_cpu_placement(root).is_none());
}

#[test]
#[ignore = "requires working bwrap namespaces"]
fn production_finish_reads_the_clone_but_not_host_files() {
    use crate::workspace::tests::{Source, git};

    let source = Source::new();
    let workspace = source.prepare(&source.snapshot("app")).unwrap();
    let root = &workspace.toplevel;
    assert_eq!(workspace.project_dir, root.join("app"));

    // Test both staging and presentation with declarative attributes, not
    // executable drivers. Only the in-clone copy should affect the result.
    let attributes = source.dir.path().canonicalize().unwrap().join("host-attrs");
    let local_attributes = root.join(".git").join("local-attrs");
    std::fs::write(
        &local_attributes,
        "change.txt text eol=lf\npresentation.txt -diff\n",
    )
    .unwrap();
    let configure = |path: &Path| {
        git(
            root,
            &[
                "config",
                "--local",
                "core.attributesFile",
                path.to_str().unwrap(),
            ],
        );
    };
    let index = std::fs::read(root.join(".git/index")).unwrap();
    std::fs::write(root.join("change.txt"), "measured\r\n").unwrap();
    std::fs::write(root.join("presentation.txt"), "shown\n").unwrap();

    configure(&local_attributes);
    let local = finish_in(Isolation::Production, &workspace).unwrap();
    let local_diff = String::from_utf8(local.diff).unwrap();
    assert!(local_diff.contains("\n+measured\n"), "{local_diff}");
    assert!(local_diff.contains("\nGIT binary patch\n"), "{local_diff}");

    std::fs::rename(&local_attributes, &attributes).unwrap();
    configure(&attributes);
    assert_eq!(
        git(root, &["check-attr", "eol", "--", "change.txt"]),
        "change.txt: eol: lf"
    );

    let result = finish_in(Isolation::Production, &workspace).unwrap();
    assert_ne!(result.final_tree, local.final_tree);
    assert_ne!(result.final_tree, workspace.start_tree);
    assert!(result.pushed_refs.is_empty());
    let diff = String::from_utf8(result.diff).unwrap();
    assert!(diff.contains("\n+measured\r\n"), "{diff}");
    assert!(diff.contains("\n+shown\n"), "{diff}");
    assert_eq!(std::fs::read(root.join(".git/index")).unwrap(), index);
}

struct Fixture {
    recorded: Recorded,
    user: tempfile::TempDir,
    agents: Arc<Mutex<Vec<Arc<ScriptedModel>>>>,
}

impl Fixture {
    async fn new() -> Self {
        let recorded = Recorded::new();
        let project = recorded.source.root().canonicalize().unwrap();
        recorded.conversation("thread-1", &project).await;
        Self {
            recorded,
            user: tempfile::tempdir().unwrap(),
            agents: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn args(&self, candidate: Option<&str>) -> EvalArgs {
        let candidate = candidate.map(|text| {
            let path = self.user.path().join("candidate.toml");
            std::fs::write(&path, text).unwrap();
            path
        });
        EvalArgs {
            thread_id: "thread-1".into(),
            candidate,
            repeat: Some(1),
            output: Some(self.user.path().join("out")),
            db: Some(self.recorded.config.db_path.clone()),
            user_config_dir: Some(self.user.path().to_path_buf()),
            ..EvalArgs::default()
        }
    }

    fn deps(&self, agent: Vec<Step>, user: Vec<Step>) -> RunnerDeps {
        let agents = Arc::clone(&self.agents);
        let credentials =
            sandbox::credential::FileCredentialStore::open(self.user.path().join("credentials"))
                .unwrap();
        RunnerDeps {
            shell_cpu_budget: None,
            env: Arc::new(routing::MapEnv::default()),
            isolation: Isolation::DirectUnchecked,
            models: Some(FixedModels {
                agent: Arc::new(move |bus| {
                    let model = ScriptedModel::new(agent.clone());
                    model.attach(bus);
                    agents.lock().unwrap().push(Arc::clone(&model));
                    model
                }),
                simulator: Arc::new(move |bus| {
                    let model = ScriptedModel::new(user.clone());
                    model.attach(bus);
                    model
                }),
            }),
            credentials: Some(Arc::new(credentials)),
            pinned: None,
            catalog: None,
            cancel: None,
        }
    }

    fn system_prompts(&self) -> Vec<String> {
        self.agents
            .lock()
            .unwrap()
            .iter()
            .map(|model| {
                let requests = model.requests();
                let system = requests[0]
                    .iter()
                    .find(|message| message.role == providers::Role::System)
                    .expect("system prompt");
                system
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect()
            })
            .collect()
    }
}

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn preflight_config(fixture: &Fixture, base_url: String) -> Config {
    let mut config = Config::default();
    config.providers.insert(
        "primary".into(),
        config::ProviderProfileConfig {
            provider_type: config::ProviderTypeConfig::OpenAiCompatible,
            api_protocol: config::ApiProtocolConfig::OpenAiCompletions,
            base_url,
            default_model: "gpt-4o".into(),
            models: ["gpt-4o", "missing"]
                .into_iter()
                .map(config::types::provider::ModelEntryConfig::enabled)
                .collect(),
            credential: config::CredentialRefConfig::Env { var: "KEY".into() },
            ..Default::default()
        },
    );
    for role in ["worker", "reviewer"] {
        config.routing.routes.insert(
            role.into(),
            vec![config::RouteCandidateConfig {
                profile: "primary".into(),
                model: Some("gpt-4o".into()),
                auto: false,
                daybreak: Default::default(),
                speed: Default::default(),
            }],
        );
    }
    std::fs::write(
        fixture.user.path().join("config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    config
}

#[tokio::test]
async fn preflight_checks_candidate_child_roles_before_starting_any_baseline() {
    let fixture = Fixture::new().await;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path("/models"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"data": [{"id": "gpt-4o"}]})),
        )
        .expect(3)
        .mount(&server)
        .await;
    let mut config = preflight_config(&fixture, server.uri());
    // A post-capture project override must not contaminate the snapshot preflight.
    let mut late = config.role_profile_config(None).unwrap();
    late.routing.routes.get_mut("worker").unwrap()[0].model = Some("missing".into());
    config.role_profiles.insert("post_capture".into(), late);
    std::fs::write(
        fixture.user.path().join("config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    let project_config = fixture.recorded.source.root().join(".agents/evorch");
    std::fs::create_dir_all(&project_config).unwrap();
    std::fs::write(
        project_config.join("config.toml"),
        "role_profile = 'post_capture'\n",
    )
    .unwrap();
    let live = load_config(
        Some(fixture.user.path()),
        Some(&fixture.recorded.source.root()),
        None,
    )
    .unwrap();
    assert_eq!(roles::role_models(&live, "worker")[0].model, "missing");
    let mut deps = fixture.deps(vec![], vec![]);
    deps.models = None;
    deps.env = Arc::new(routing::MapEnv::from_iter([("KEY", "fixture-secret")]));
    let args = fixture.args(Some(
        "[routing.routes]\nreviewer = [{ profile = \"primary\", model = \"missing\" }]\n\
         [role_profiles.post_capture.routing.routes]\nreviewer = [{ profile = \"primary\", model = \"missing-live\" }]\n",
    ));
    let output = args.output.clone().unwrap();
    let error = run(args, deps, |_| panic!("no replay may start"))
        .await
        .unwrap_err();
    assert!(matches!(error, EvalError::Preflight { .. }), "{error}");
    let report = read_json(&output.join(preflight::REPORT_FILE));
    assert!(report["checks"][0]["error"].is_null(), "{report}");
    assert!(
        report["checks"][1]["error"]
            .as_str()
            .unwrap()
            .contains("not advertised"),
        "{report}"
    );
    assert_eq!(report["checks"][1]["label"], CANDIDATE);
    assert!(!output.join("runs").exists());
    let manifest = read_json(&output.join(output::MANIFEST_FILE));
    assert_eq!(manifest["runs"], serde_json::json!([]));
    assert!(manifest["finished_at"].is_string());
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.method == "GET")
    );
    let reports = crate::report::report(
        crate::ReportArgs {
            dirs: vec![output.clone()],
            user_config_dir: Some(fixture.user.path().into()),
            ..Default::default()
        },
        &crate::ReportDeps {
            env: Arc::new(routing::MapEnv::default()),
            judge: Some(Arc::new(|_| panic!("no failed preflight may be judged"))),
            credentials: None,
            catalog: None,
        },
    )
    .await
    .unwrap();
    assert!(reports[0].pairs.is_empty());
    assert!(reports[0].warnings.iter().any(|warning| warning.kind
        == crate::report::WarningKind::PreflightFailed
        && warning.message.contains("missing")));
    let markdown = std::fs::read_to_string(output.join(output::REPORT_MARKDOWN_FILE)).unwrap();
    assert!(markdown.contains("no samples compared"), "{markdown}");
    assert!(!output.join("preflight-workspace").exists());
}

#[tokio::test]
async fn preflight_checks_user_simulator_before_starting_replays() {
    let fixture = Fixture::new().await;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path("/models"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"data": [{"id": "gpt-4o"}]})),
        )
        .expect(2)
        .mount(&server)
        .await;
    let mut config = preflight_config(&fixture, server.uri());
    config.routing.routes.insert(
        "simulator".into(),
        vec![config::RouteCandidateConfig {
            profile: "primary".into(),
            model: Some("missing".into()),
            auto: false,
            daybreak: Default::default(),
            speed: Default::default(),
        }],
    );
    config.eval.user_simulator = Some(config::RoleBindingConfig {
        models: vec![config::ChainEntryConfig::route("simulator")],
        ..Default::default()
    });
    std::fs::write(
        fixture.user.path().join("config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    let mut deps = fixture.deps(vec![], vec![]);
    deps.models = None;
    deps.env = Arc::new(routing::MapEnv::from_iter([("KEY", "fixture-secret")]));
    let args = fixture.args(None);
    let output = args.output.clone().unwrap();
    let error = run(args, deps, |_| panic!("no replay may start"))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("user_simulator"), "{error}");
    let report = read_json(&output.join(preflight::REPORT_FILE));
    assert!(report["checks"][0]["error"].is_null(), "{report}");
    assert!(report["checks"][1]["error"].is_string(), "{report}");
    assert!(!output.join("runs").exists());
}

const MANAGED_PROFILE: &str = "claude-personal";
static MANAGED_BUNDLE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn add_managed_sdk_simulator(config: &mut Config) {
    config.providers.insert(
        MANAGED_PROFILE.into(),
        toml::from_str(
            r#"
type = "anthropic-subscription"
credential = { type = "keyring", service = "evorch", account = "claude" }
models = ["claude-sonnet-4-5"]
default_model = "claude-sonnet-4-5"
"#,
        )
        .unwrap(),
    );
    config.routing.routes.insert(
        "simulator".into(),
        vec![config::RouteCandidateConfig {
            profile: MANAGED_PROFILE.into(),
            model: Some("claude-sonnet-4-5".into()),
            auto: false,
            daybreak: Default::default(),
            speed: Default::default(),
        }],
    );
    config.eval.user_simulator = Some(config::RoleBindingConfig {
        models: vec![config::ChainEntryConfig::route("simulator")],
        ..Default::default()
    });
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn eval_models_build_a_managed_sdk_profile_from_the_user_config_dir() {
    let _bundle_guard = MANAGED_BUNDLE_TEST_LOCK.lock().await;
    providers::provider::claude_agent_sdk::set_managed_bundle_for_tests(Some(
        "/nonexistent/managed-bundle".into(),
    ));
    let fixture = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    add_managed_sdk_simulator(&mut config);
    config
        .routing
        .routes
        .insert("worker".into(), config.routing.routes["simulator"].clone());
    let credentials: Arc<dyn CredentialStore> = Arc::new(
        sandbox::credential::FileCredentialStore::open(fixture.path().join("credentials")).unwrap(),
    );
    let env: Arc<dyn EnvLookup> = Arc::new(routing::MapEnv::default());
    let bus = Arc::new(EventBus::new(BUS_CAPACITY));
    let model =
        configured_routed_model(&config, Some(fixture.path()), &credentials, &env, &bus).unwrap();
    // Built from the profile directory below the user configuration directory: it asks for the
    // sign-in, not for a build that carries the SDK.
    assert_eq!(
        AgentModel::new_run_setup_problem(model.as_ref(), MANAGED_PROFILE),
        Some(event_bus::setup_required::sign_in_required(MANAGED_PROFILE))
    );
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn preflight_rejects_a_user_simulator_whose_profile_is_not_set_up() {
    let _bundle_guard = MANAGED_BUNDLE_TEST_LOCK.lock().await;
    providers::provider::claude_agent_sdk::set_managed_bundle_for_tests(Some(
        "/nonexistent/managed-bundle".into(),
    ));
    let fixture = Fixture::new().await;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path("/models"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"data": [{"id": "gpt-4o"}]})),
        )
        .mount(&server)
        .await;
    let mut config = preflight_config(&fixture, server.uri());
    add_managed_sdk_simulator(&mut config);
    std::fs::write(
        fixture.user.path().join("config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    let mut deps = fixture.deps(vec![], vec![]);
    deps.models = None;
    deps.env = Arc::new(routing::MapEnv::from_iter([("KEY", "fixture-secret")]));
    let args = fixture.args(None);
    let output = args.output.clone().unwrap();
    let error = run(args, deps, |_| panic!("no replay may start"))
        .await
        .unwrap_err();
    assert!(matches!(error, EvalError::Preflight { .. }), "{error}");
    let sign_in = event_bus::setup_required::sign_in_required(MANAGED_PROFILE);
    assert!(
        error
            .to_string()
            .contains(&format!("user_simulator: {sign_in}")),
        "{error}"
    );
    let report = read_json(&output.join(preflight::REPORT_FILE));
    assert!(report["checks"][0]["error"].is_null(), "{report}");
    assert_eq!(report["checks"][1]["label"], "user_simulator");
    assert_eq!(report["checks"][1]["error"], sign_in.as_str());
    assert!(!output.join("runs").exists());
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.method == "GET")
    );
}

#[tokio::test]
async fn preflight_rejects_a_user_simulator_when_sdk_bundle_is_not_set_up() {
    let _bundle_guard = MANAGED_BUNDLE_TEST_LOCK.lock().await;
    providers::provider::claude_agent_sdk::set_managed_bundle_for_tests(None);
    let fixture = Fixture::new().await;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path("/models"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"data": [{"id": "gpt-4o"}]})),
        )
        .mount(&server)
        .await;
    let mut config = preflight_config(&fixture, server.uri());
    add_managed_sdk_simulator(&mut config);
    std::fs::write(
        fixture.user.path().join("config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    let mut deps = fixture.deps(vec![], vec![]);
    deps.models = None;
    deps.env = Arc::new(routing::MapEnv::from_iter([("KEY", "fixture-secret")]));
    let args = fixture.args(None);
    let output = args.output.clone().unwrap();
    let error = run(args, deps, |_| panic!("no replay may start"))
        .await
        .unwrap_err();
    assert!(matches!(error, EvalError::Preflight { .. }), "{error}");
    let not_set_up = event_bus::setup_required::sdk_not_set_up(MANAGED_PROFILE);
    assert!(
        error
            .to_string()
            .contains(&format!("user_simulator: {not_set_up}")),
        "{error}"
    );
    let report = read_json(&output.join(preflight::REPORT_FILE));
    assert!(report["checks"][0]["error"].is_null(), "{report}");
    assert_eq!(report["checks"][1]["label"], "user_simulator");
    assert_eq!(report["checks"][1]["error"], not_set_up.as_str());
    assert!(!output.join("runs").exists());
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.method == "GET")
    );
}

fn conversation_only_config(fixture: &Fixture, base_url: String) -> Config {
    let mut config = preflight_config(fixture, base_url);
    let chat = config.routing.routes.remove("worker").unwrap();
    config.routing.routes.insert("chat".into(), chat);
    config.agents.worker.categories.insert(
        CategoryId::Conversation.to_string(),
        config::CategoryBindingConfig {
            models: vec![config::ChainEntryConfig::route("chat")],
            ..Default::default()
        }
        .into(),
    );
    config
}

#[tokio::test]
async fn preflight_simulator_base_cannot_be_masked_by_conversation_category() {
    let fixture = Fixture::new().await;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path("/models"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"data": [{"id": "gpt-4o"}]})),
        )
        .mount(&server)
        .await;
    let config = conversation_only_config(&fixture, server.uri());
    std::fs::write(
        fixture.user.path().join("config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    let mut deps = fixture.deps(vec![], vec![]);
    deps.models = None;
    deps.env = Arc::new(routing::MapEnv::from_iter([("KEY", "fixture-secret")]));
    let args = fixture.args(None);
    let dir = args.output.clone().unwrap();

    let error = run(args, deps, |_| panic!("no replay may start"))
        .await
        .unwrap_err();
    assert!(matches!(error, EvalError::Preflight { .. }), "{error}");
    assert!(error.to_string().contains("user_simulator"), "{error}");
    let evidence = read_json(&dir.join(preflight::REPORT_FILE));
    assert!(evidence["checks"][0]["error"].is_null(), "{evidence}");
    assert_eq!(
        evidence["checks"][0]["bindings"],
        serde_json::json!([{"role": "worker", "category": "conversation"}])
    );
    assert_eq!(evidence["checks"][1]["label"], "user_simulator");
    assert_eq!(
        evidence["checks"][1]["bindings"],
        serde_json::json!([{"role": "worker", "category": null}])
    );
    assert!(
        evidence["checks"][1]["error"]
            .as_str()
            .unwrap()
            .contains("worker"),
        "{evidence}"
    );
    assert_eq!(
        read_json(&dir.join(output::MANIFEST_FILE))["runs"],
        serde_json::json!([])
    );
    assert!(!dir.join("runs").exists());
    let requests = server.received_requests().await.unwrap();
    assert!(
        !requests.is_empty(),
        "the conversation binding was verified"
    );
    assert!(requests.iter().all(|request| request.method == "GET"));
}

#[tokio::test]
async fn preflight_accepts_explicit_simulator_with_conversation_only_worker() {
    let fixture = Fixture::new().await;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path("/models"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"data": [{"id": "gpt-4o"}]})),
        )
        .expect(2)
        .mount(&server)
        .await;
    let mut config = conversation_only_config(&fixture, server.uri());
    config.eval.user_simulator = Some(config::RoleBindingConfig {
        models: vec![config::ChainEntryConfig::route("chat")],
        ..Default::default()
    });
    std::fs::write(
        fixture.user.path().join("config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    let mut deps = fixture.deps(vec![], vec![]);
    deps.models = None;
    deps.env = Arc::new(routing::MapEnv::from_iter([("KEY", "fixture-secret")]));
    let database = storage::Database::open_read_only(&fixture.recorded.config.db_path).unwrap();
    let thread = OriginalThread::load(&database, "thread-1").unwrap();
    let context = Context {
        identity: CommitIdentity::from_host(&thread.source_toplevel),
        thread,
        user_config_dir: Some(fixture.user.path().into()),
        budget: config.eval.budget.clone(),
        verify: None,
        verify_timeout: verify::DEFAULT_TIMEOUT,
        simulator: simulator_config(&config).0,
        inputs_guard: pins::Guard {
            user_config_dir: Some(fixture.user.path().into()),
            check: pins::Check::Reload {
                project_root: fixture.user.path().into(),
                common: None,
                candidate: None,
            },
            probe: None,
            pinned: pins::collect(
                Some(fixture.user.path()),
                fixture.user.path(),
                None,
                None,
                None,
            )
            .unwrap(),
        },
        trust: ProjectTrust::Unapproved,
        credentials: Arc::clone(deps.credentials.as_ref().unwrap()),
        deps,
    };
    let evidence = preflight::check(
        &context,
        &[(BASELINE, &config)],
        &fixture.user.path().join("out"),
    )
    .await;
    assert!(evidence.failure().is_none(), "{:?}", evidence.failure());
    let evidence = serde_json::to_value(evidence).unwrap();
    assert_eq!(evidence["checks"][1]["label"], "user_simulator");
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.method == "GET")
    );
}

#[tokio::test]
async fn preflight_changed_child_base_cannot_be_masked_by_a_category() {
    let fixture = Fixture::new().await;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path("/models"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"data": [{"id": "gpt-4o"}]})),
        )
        .mount(&server)
        .await;
    let mut config = preflight_config(&fixture, server.uri());
    config.routing.routes.remove("reviewer");
    config.agents.reviewer.categories.insert(
        "tool-execution".into(),
        config::CategoryBindingConfig {
            models: vec![config::ChainEntryConfig::route("worker")],
            ..Default::default()
        },
    );
    std::fs::write(
        fixture.user.path().join("config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    let mut deps = fixture.deps(vec![], vec![]);
    deps.models = None;
    deps.env = Arc::new(routing::MapEnv::from_iter([("KEY", "fixture-secret")]));
    let args = fixture.args(Some("[agents.reviewer.generation]\ntemperature = 0.5\n"));
    let dir = args.output.clone().unwrap();

    let error = run(args, deps, |_| panic!("no replay may start"))
        .await
        .unwrap_err();
    assert!(matches!(error, EvalError::Preflight { .. }), "{error}");
    let evidence = read_json(&dir.join(preflight::REPORT_FILE));
    for check in &evidence["checks"].as_array().unwrap()[..2] {
        assert!(
            check["error"].as_str().unwrap().contains("reviewer"),
            "{evidence}"
        );
    }
    assert_eq!(
        read_json(&dir.join(output::MANIFEST_FILE))["runs"],
        serde_json::json!([])
    );
    assert!(!dir.join("runs").exists());
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.method == "GET")
    );
}

async fn rejects_undefined_route_before_replay(overlay: &str, role: &str) {
    let fixture = Fixture::new().await;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path("/models"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"data": [{"id": "gpt-4o"}]})),
        )
        .mount(&server)
        .await;
    preflight_config(&fixture, server.uri());
    let mut deps = fixture.deps(vec![], vec![]);
    deps.models = None;
    deps.env = Arc::new(routing::MapEnv::from_iter([("KEY", "fixture-secret")]));
    let args = fixture.args(Some(overlay));
    let output = args.output.clone().unwrap();

    let error = run(args, deps, |_| {
        panic!("no baseline or candidate replay may start")
    })
    .await
    .unwrap_err();
    assert!(matches!(error, EvalError::Preflight { .. }), "{error}");
    let report = read_json(&output.join(preflight::REPORT_FILE));
    assert!(report["checks"][0]["error"].is_null(), "{report}");
    let reason = report["checks"][1]["error"].as_str().unwrap();
    assert!(reason.contains("typo") && reason.contains(role), "{report}");
    assert_eq!(report["checks"][1]["label"], CANDIDATE);
    assert_eq!(
        read_json(&output.join(output::MANIFEST_FILE))["runs"],
        serde_json::json!([])
    );
    assert!(!output.join("runs").exists());
    let requests = server.received_requests().await.unwrap();
    assert!(
        !requests.is_empty(),
        "the valid baseline catalog was checked"
    );
    assert!(
        requests.iter().all(|request| request.method == "GET"),
        "no inference requests: {requests:?}"
    );
}

#[tokio::test]
async fn preflight_rejects_undefined_child_head_before_any_replay() {
    rejects_undefined_route_before_replay(
        "[agents.reviewer]\nmodels = [{ route = 'typo' }]\n",
        "reviewer",
    )
    .await;
}

#[tokio::test]
async fn preflight_rejects_undefined_child_fallback_before_any_replay() {
    rejects_undefined_route_before_replay(
        "[agents.reviewer]\nmodels = [{ route = 'reviewer' }, { route = 'typo' }]\n",
        "reviewer",
    )
    .await;
}

#[tokio::test]
async fn preflight_rejects_undefined_category_fallback_before_any_replay() {
    rejects_undefined_route_before_replay(
        "[agents.worker.categories.quick]\nmodels = [{ route = 'worker' }, { route = 'typo' }]\n",
        "worker",
    )
    .await;
}

#[tokio::test]
async fn baseline_and_candidate_replays_each_leave_their_results() {
    // Given: a recorded thread, an agent that writes a file, and a user who then finishes.
    let fixture = Fixture::new().await;
    let overlay = "[agents.worker.generation]\ntemperature = 0.2\n";
    let deps = fixture.deps(
        vec![
            tool(
                "write",
                serde_json::json!({"path": "notes.txt", "content": "replayed\n"}),
            ),
            text("wrote the notes"),
        ],
        vec![decision("finish", "")],
    );
    let mut reported = Vec::new();

    // When: the evaluation runs once per configuration.
    let evaluation = run(fixture.args(Some(overlay)), deps, |report| {
        reported.push(format!("{}-{}", report.label, report.index));
    })
    .await
    .unwrap();

    // Then: both replays completed, in order, each with its own files and nonce.
    assert_eq!(reported, ["baseline-1", "candidate-1"]);
    let manifest = read_json(&evaluation.dir.join(output::MANIFEST_FILE));
    assert_eq!(manifest["thread_id"], "thread-1");
    assert_eq!(manifest["candidate_overlay"], overlay);
    assert_eq!(
        manifest["configurations"],
        serde_json::json!([BASELINE, CANDIDATE])
    );
    assert!(
        manifest["simulator"]["source"]
            .as_str()
            .unwrap()
            .contains("unset")
    );
    assert!(manifest["finished_at"].is_string());
    let nonces: Vec<&str> = manifest["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|run| run["nonce"].as_str().unwrap())
        .collect();
    assert_eq!(nonces.len(), 2);
    assert_ne!(nonces[0], nonces[1]);
    let prompts = fixture.system_prompts();
    for (prompt, nonce) in prompts.iter().zip(&nonces) {
        assert!(prompt.contains(&format!("Run identifier: {nonce}")));
    }
    assert!(!evaluation.dir.join("preflight-workspace").exists());
    for report in &evaluation.runs {
        assert!(!report.dir.join("workspace").exists());
        assert_eq!(
            report.outcome.status,
            Status::Completed,
            "{}",
            report.outcome.reason
        );
        let outcome = read_json(&report.dir.join(output::OUTCOME_FILE));
        assert_eq!(outcome["status"], "completed");
        let conversation = read_json(&report.dir.join(output::CONVERSATION_FILE));
        assert_eq!(
            conversation[0],
            serde_json::json!({"kind": "user", "text": "fix the bug"})
        );
        let diff = std::fs::read_to_string(report.dir.join(output::DIFF_FILE)).unwrap();
        assert!(
            diff.contains("b/notes.txt") && diff.contains("+replayed"),
            "{diff}"
        );
        let database =
            storage::Database::open_read_only(&report.dir.join(output::DATABASE_FILE)).unwrap();
        assert!(database.thread_start_state("thread-1").unwrap().is_some());
        let runs = database.persisted_run_ids().unwrap();
        let [root] = runs.as_slice() else {
            panic!("one replay run: {runs:?}");
        };
        let inspected = database.inspect_run(root, false).unwrap();
        assert!(inspected["context"].is_object(), "{inspected}");
        assert!(
            !inspected["usage_requests"].as_array().unwrap().is_empty(),
            "{inspected}"
        );
    }
}

#[tokio::test]
async fn replay_keeps_reviewed_fetch_but_not_shell_file_or_browser_escape() {
    use serde_json::json;
    let tool_result = |requests: &[Vec<providers::Message>], call: &str| {
        requests
            .iter()
            .flatten()
            .flat_map(|m| &m.content)
            .find_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                } if tool_call_id == call => {
                    Some((serde_json::to_string(content).unwrap(), *is_error))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing {call}"))
    };
    for role in [Role::WebResearcher, Role::Worker] {
        let fixture = Fixture::new().await;
        let project = fixture.recorded.source.root().canonicalize().unwrap();
        fixture
            .recorded
            .turn_for_role("review-replay", &project, role)
            .await;
        let outside = tempfile::tempdir().unwrap();
        let marker = outside.path().join("marker.txt");
        let secret = outside.path().join("outside.txt");
        std::fs::write(&secret, "outside fixture body").unwrap();
        // A reserved blocked address: successful review reaches NetworkGuard, not an external server.
        const URL: &str = "https://100.64.0.1/test";
        let commands = if role == Role::WebResearcher {
            vec![
                tool("web_fetch", json!({"url":URL})),
                text(
                    r#"{"approve":true,"reason":"test fetch","risk_level":"low","scope_match":"full"}"#,
                ),
                tool(
                    "read",
                    json!({"path":secret,"sandbox_access":"unsandboxed","justification":"review test"}),
                ),
                tool("browser_navigate", json!({"url":URL})),
                tool("browser_upload_file", json!({"ref":"e1","paths":[secret]})),
            ]
        } else {
            vec![
                tool(
                    "shell",
                    json!({
                        "command": format!("touch '{}'", marker.display()),
                        "sandbox_access":"unsandboxed","justification":"review test"
                    }),
                ),
                tool(
                    "write",
                    json!({"path":marker,"content":"no","sandbox_access":"unsandboxed","justification":"review test"}),
                ),
            ]
        };
        let mut args = fixture.args(None);
        args.thread_id = "review-replay".into();
        let evaluation = run(
            args,
            fixture.deps(
                commands.into_iter().chain([text("done")]).collect(),
                vec![decision("finish", "")],
            ),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(evaluation.runs[0].outcome.status, Status::Completed);
        let requests = fixture.agents.lock().unwrap()[0].requests();
        if role == Role::WebResearcher {
            let review = serde_json::to_string(&requests[1]).unwrap();
            assert!(
                review.contains("web_fetch") && review.contains(URL),
                "{review}"
            );
            let (fetch, failed_guard) = tool_result(&requests, "call-1");
            assert!(failed_guard && fetch.contains("遮断対象 IP"), "{fetch}");
            let (read, denied) = tool_result(&requests, "call-3");
            assert!(
                denied && read.contains("disabled") && !read.contains("outside fixture body"),
                "{read}"
            );
            assert!(tool_result(&requests, "call-4").1);
            assert!(tool_result(&requests, "call-5").1);
        } else {
            for id in ["call-1", "call-2"] {
                let (reason, denied) = tool_result(&requests, id);
                assert!(denied && reason.contains("disabled"), "{reason}");
            }
        }
        assert!(!marker.exists());
    }
}

#[tokio::test]
async fn verification_runs_in_each_final_workspace_and_the_manifest_keeps_the_inputs() {
    // Given: an agent that writes a file, a problem statement, a candidate that changes the
    // reviewer, and verification commands that pass only on the replay's final state.
    let fixture = Fixture::new().await;
    let overlay = "[agents.reviewer.generation]\ntemperature = 0.2\n";
    let steps = || {
        vec![
            tool(
                "write",
                serde_json::json!({"path": "notes.txt", "content": "replayed\n"}),
            ),
            text("wrote the notes"),
        ]
    };
    let mut passing = fixture.args(Some(overlay));
    passing.problem = Some("the notes were missing".into());
    passing.verify = Some("grep -q replayed notes.txt".into());
    let mut failing = fixture.args(None);
    failing.output = Some(fixture.user.path().join("failing"));
    failing.verify = Some("test -f missing.txt".into());

    // When: both evaluations run.
    let passed = run(
        passing,
        fixture.deps(steps(), vec![decision("finish", "")]),
        |_| {},
    )
    .await
    .unwrap();
    let failed = run(
        failing,
        fixture.deps(steps(), vec![decision("finish", "")]),
        |_| {},
    )
    .await
    .unwrap();

    // Then: every replay records its verification, and the manifest keeps what the report needs.
    for report in &passed.runs {
        let verification = report.outcome.verification.as_ref().unwrap();
        assert!(verification.passed, "{verification:?}");
        let outcome = read_json(&report.dir.join(output::OUTCOME_FILE));
        assert_eq!(outcome["verification"]["exit_code"], 0);
    }
    let verification = failed.runs[0].outcome.verification.as_ref().unwrap();
    assert!(!verification.passed);
    assert_eq!(verification.exit_code, Some(1));
    let manifest = read_json(&passed.dir.join(output::MANIFEST_FILE));
    assert_eq!(manifest["problem"], "the notes were missing");
    assert_eq!(manifest["verify"], "grep -q replayed notes.txt");
    assert_eq!(manifest["original_turns"][0]["text"], "fix the bug");
    assert_eq!(manifest["swapped_roles"][0]["role"], "reviewer");
    assert_eq!(manifest["swapped_roles"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_cancel_during_the_first_replay_leaves_it_incomplete_and_starts_no_other() {
    // Given: a baseline and a candidate, and an agent whose first request never answers.
    let fixture = Fixture::new().await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let mut deps = fixture.deps(
        vec![Step::Gated {
            entered: Arc::clone(&entered),
            release: Arc::new(tokio::sync::Notify::new()),
            then: Box::new(Step::Hang),
        }],
        Vec::new(),
    );
    let (cancel, signal) = tokio::sync::watch::channel(false);
    deps.cancel = Some(signal);
    let overlay = "[agents.worker.generation]\ntemperature = 0.2\n";

    // When: a stop is asked while that request is in flight.
    let (result, ()) = tokio::join!(run(fixture.args(Some(overlay)), deps, |_| {}), async {
        entered.notified().await;
        cancel.send_replace(true);
    });

    // Then: the evaluation returns with the baseline incomplete, and the candidate never ran.
    let evaluation = result.unwrap();
    let [report] = evaluation.runs.as_slice() else {
        panic!("only the baseline ran: {:?}", evaluation.runs.len());
    };
    assert_eq!(report.outcome.status, Status::Incomplete);
    assert!(
        report.outcome.reason.contains("cancelled"),
        "{}",
        report.outcome.reason
    );
    assert_eq!(fixture.agents.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_unrebuildable_start_is_refused_before_any_replay() {
    // Given: a recorded thread whose source repository has since lost its history.
    let fixture = Fixture::new().await;
    std::fs::remove_dir_all(fixture.recorded.source.root().join(".git")).unwrap();

    // When: the evaluation is started.
    let error = run(
        fixture.args(None),
        fixture.deps(Vec::new(), Vec::new()),
        |_| panic!("no replay may start"),
    )
    .await
    .unwrap_err();

    // Then: the project configuration the replays would load cannot be resolved, so the
    // evaluation is refused with the reason, and no model was built or output written.
    assert!(
        matches!(&error, EvalError::Usage(text) if text.contains("cannot be rebuilt")),
        "{error}"
    );
    assert!(fixture.agents.lock().unwrap().is_empty());
    assert!(!fixture.user.path().join("out").exists());
}

#[tokio::test]
async fn unusable_overlays_and_used_output_directories_are_refused_before_replaying() {
    // Given: an overlay that changes trusted tools, and an output directory already in use.
    let fixture = Fixture::new().await;
    let tools = fixture.args(Some("[tools.browser]\nenabled = true\n"));
    let used = fixture.args(None);
    let output = used.output.clone().unwrap();
    std::fs::create_dir_all(&output).unwrap();
    std::fs::write(output.join("previous.txt"), "keep").unwrap();

    // When: each evaluation is started.
    let tools = run(tools, fixture.deps(Vec::new(), Vec::new()), |_| {}).await;
    let used = run(used, fixture.deps(Vec::new(), Vec::new()), |_| {}).await;

    // Then: both are refused and nothing was replayed or overwritten.
    assert!(matches!(tools, Err(EvalError::Overlay(_))), "{tools:?}");
    assert!(matches!(used, Err(EvalError::Io(_))), "{used:?}");
    assert!(!output.join("runs").exists());
    assert_eq!(
        std::fs::read_to_string(output.join("previous.txt")).unwrap(),
        "keep"
    );
    assert!(fixture.agents.lock().unwrap().is_empty());
}

#[test]
fn simulator_uses_its_binding_or_reports_the_worker_fallback() {
    // Given: a configuration without and with an `eval.user_simulator` binding.
    let base = Config::default();
    let mut bound = Config::default();
    bound.eval.user_simulator = Some(config::RoleBindingConfig {
        preset: Some("simulator".into()),
        ..config::RoleBindingConfig::default()
    });

    // When: the simulator configuration is derived.
    let (fallback, fallback_summary) = simulator_config(&base);
    let (config, summary) = simulator_config(&bound);

    // Then: the binding takes the worker slot, or the worker binding is named as the source.
    assert_eq!(fallback.agents.worker.base, base.agents.worker.base);
    assert!(fallback_summary.source.contains("unset"));
    assert_eq!(
        config.agents.worker.base.preset.as_deref(),
        Some("simulator")
    );
    assert_eq!(summary.source, "eval.user_simulator");
}

#[tokio::test]
async fn live_preflight_and_replay_cleanup_preserve_report_inputs_or_keep_clones() {
    use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
    for keep_workspace in [false, true] {
        let fixture = Fixture::new().await;
        let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
            vec![
                ScriptedResponse::text_stream("agent", "gpt-4o", ["done"]),
                ScriptedResponse::text_stream(
                    "simulator",
                    "gpt-4o",
                    [r#"{"action":"finish","text":"","reason":"done"}"#],
                ),
            ],
            vec!["gpt-4o".into()],
        );
        preflight_config(&fixture, mock.base_url());
        let mut deps = fixture.deps(vec![], vec![]);
        deps.models = None;
        deps.env = Arc::new(routing::MapEnv::from_iter([("KEY", "fixture-secret")]));
        let mut args = fixture.args(None);
        args.keep_workspace = keep_workspace;
        let evaluation = run(args, deps, |report| {
            assert!(
                report.dir.join("workspace").is_dir(),
                "still in use until all callbacks finish"
            );
        })
        .await
        .unwrap();
        assert_eq!(
            evaluation.runs[0].outcome.status,
            Status::Completed,
            "{:?}",
            evaluation.runs[0].outcome
        );
        assert_eq!(
            evaluation.dir.join("preflight-workspace").is_dir(),
            keep_workspace
        );
        assert_eq!(
            evaluation.runs[0].dir.join("workspace").is_dir(),
            keep_workspace
        );
        let reports = crate::report(
            crate::ReportArgs {
                dirs: vec![evaluation.dir.clone()],
                user_config_dir: Some(fixture.user.path().into()),
                ..Default::default()
            },
            &crate::ReportDeps {
                env: Arc::new(routing::MapEnv::default()),
                judge: Some(Arc::new(|_| panic!("baseline only: no comparison"))),
                credentials: None,
                catalog: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(reports.len(), 1);
        for name in [
            output::MANIFEST_FILE,
            preflight::REPORT_FILE,
            output::REPORT_JSON_FILE,
            output::REPORT_MARKDOWN_FILE,
        ] {
            assert!(evaluation.dir.join(name).is_file(), "{name}");
        }
        for name in [
            output::DATABASE_FILE,
            output::DIFF_FILE,
            output::CONVERSATION_FILE,
            output::OUTCOME_FILE,
        ] {
            assert!(evaluation.runs[0].dir.join(name).is_file(), "{name}");
        }
    }
}

#[tokio::test]
async fn write_failure_also_reaches_cleanup_without_hiding_the_error() {
    let fixture = Fixture::new().await;
    let args = fixture.args(None);
    let dir = args.output.clone().unwrap();
    let error = run(
        args,
        fixture.deps(vec![text("done")], vec![decision("finish", "")]),
        |_| {
            // Force the final manifest write to fail after a real replay.
            std::fs::remove_file(dir.join(output::MANIFEST_FILE)).unwrap();
            std::fs::create_dir(dir.join(output::MANIFEST_FILE)).unwrap();
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(error, EvalError::Io(_)), "{error}");
    assert!(!dir.join("runs/baseline-1/workspace").exists());
    assert!(dir.join("runs/baseline-1/outcome.json").is_file());
}

#[tokio::test]
async fn cleanup_failure_does_not_change_success_and_keep_applies_to_failure() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new().await;
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("sentinel"), "safe").unwrap();
    let mut cleanup_failed = false;
    let evaluation = run_with_cleanup(
        fixture.args(None),
        fixture.deps(vec![text("done")], vec![decision("finish", "")]),
        |report| {
            // Swap after cleanup opens the descriptor: removal must fail rather
            // than unlink the replacement, without changing evaluation success.
            let target = outside.path().to_owned();
            crate::cleanup::on_workspace_opened(move |workspace| {
                std::fs::rename(workspace, workspace.with_file_name("moved")).unwrap();
                symlink(target, workspace).unwrap();
            });
            let busy = crate::cleanup::clean(&[report.dir.parent().unwrap().parent().unwrap().to_owned()], None, Default::default());
            assert!(matches!(&busy.entries[0].action, crate::cleanup::Action::Skip(reason) if reason == "busy"));
        },
        |_, report| cleanup_failed = report.has_failures(),
    )
    .await
    .unwrap();
    assert!(cleanup_failed);
    assert_eq!(evaluation.runs[0].outcome.status, Status::Completed);
    assert_eq!(
        std::fs::read_to_string(outside.path().join("sentinel")).unwrap(),
        "safe"
    );
    // A replay failure after prepare still keeps a real clone when requested.
    for keep_workspace in [false, true] {
        let mut args = fixture.args(None);
        args.output = Some(fixture.user.path().join(if keep_workspace {
            "kept-failure"
        } else {
            "cleaned-failure"
        }));
        args.keep_workspace = keep_workspace;
        // All structured retries receive invalid simulator JSON.
        let deps = fixture.deps(vec![text("done")], vec![text("invalid"); 3]);
        let evaluation = run(args, deps, |_| {}).await.unwrap();
        assert_eq!(evaluation.runs[0].outcome.status, Status::Failed);
        assert_eq!(
            evaluation.runs[0].dir.join("workspace").is_dir(),
            keep_workspace
        );
    }
}

fn write_check() -> storage::eval_sample::Check {
    storage::eval_sample::Check::SuccessfulCalls {
        tool: "write".into(),
        min: Some(1),
        max: None,
        scope: storage::eval_sample::CheckScope::Tree,
        calls: storage::eval_sample::CallRange::Direct,
    }
}

fn pinned_sample(tags: &[&str]) -> storage::eval_sample::EvalSample {
    storage::eval_sample::EvalSample {
        tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
        checks: vec![write_check()],
        ..storage::eval_sample::EvalSample::new(
            "thread-1".into(),
            "the notes were missing".into(),
            Vec::new(),
            1,
        )
    }
}

fn writes_notes() -> Vec<Step> {
    vec![
        tool(
            "write",
            serde_json::json!({"path": "notes.txt", "content": "replayed\n"}),
        ),
        text("wrote the notes"),
    ]
}

#[tokio::test]
async fn the_manifest_pins_the_sample_as_it_was_at_the_start() {
    // Given: a thread with a sample that declares a check.
    let fixture = Fixture::new().await;
    let handle = fixture.recorded.storage.handle();
    let at_start = pinned_sample(&["first"]);
    handle.save_eval_sample(at_start.clone()).unwrap();

    // When: an evaluation runs and the sample is edited afterwards.
    let evaluation = run(
        fixture.args(None),
        fixture.deps(writes_notes(), vec![decision("finish", "")]),
        |_| {},
    )
    .await
    .unwrap();
    handle.save_eval_sample(pinned_sample(&["second"])).unwrap();

    // Then: the manifest still holds the sample, its checks and its hash from the start.
    let manifest = read_json(&evaluation.dir.join(output::MANIFEST_FILE));
    assert_eq!(manifest["sample"]["hash"], at_start.content_hash());
    assert_eq!(
        manifest["sample"]["sample"]["tags"],
        serde_json::json!(["first"])
    );
    assert_eq!(manifest["sample"]["sample"]["checks"][0]["tool"], "write");
    assert_ne!(
        manifest["sample"]["hash"],
        pinned_sample(&["second"]).content_hash()
    );
}

#[tokio::test]
async fn an_evaluation_of_a_thread_without_a_sample_pins_none() {
    let fixture = Fixture::new().await;

    let evaluation = run(
        fixture.args(None),
        fixture.deps(writes_notes(), vec![decision("finish", "")]),
        |_| {},
    )
    .await
    .unwrap();

    let manifest = read_json(&evaluation.dir.join(output::MANIFEST_FILE));
    assert!(manifest.get("sample").is_none(), "{manifest}");
}

#[tokio::test]
async fn checks_only_regrades_recorded_runs_without_asking_any_model() {
    // Given: a finished evaluation that pinned a sample whose check the replay satisfies.
    let fixture = Fixture::new().await;
    fixture
        .recorded
        .storage
        .handle()
        .save_eval_sample(pinned_sample(&[]))
        .unwrap();
    let evaluation = run(
        fixture.args(None),
        fixture.deps(writes_notes(), vec![decision("finish", "")]),
        |_| {},
    )
    .await
    .unwrap();
    let models_before = fixture.agents.lock().unwrap().len();
    let manifest_before = std::fs::read(evaluation.dir.join(output::MANIFEST_FILE)).unwrap();

    // When: the directory is graded again from its evidence.
    let reports = crate::report::checks_only_pinned(
        vec![output::PinnedDir::open_path(&evaluation.dir).unwrap()],
        None,
        |_| {},
    )
    .await
    .unwrap();

    // Then: the replay passes its check on a complete record, the result has its own
    // files, and neither the manifest nor a report.json was written or changed.
    let [report] = reports.as_slice() else {
        panic!("one report: {reports:?}");
    };
    assert_eq!(report.basis, crate::report::Basis::Pinned);
    assert_eq!(
        report.runs[0].grading.quality(),
        crate::checks::Quality::Pass
    );
    assert!(evaluation.dir.join(report.file_name("json")).is_file());
    assert!(evaluation.dir.join(report.file_name("md")).is_file());
    assert!(!evaluation.dir.join(output::REPORT_JSON_FILE).exists());
    assert_eq!(
        std::fs::read(evaluation.dir.join(output::MANIFEST_FILE)).unwrap(),
        manifest_before
    );
    assert_eq!(fixture.agents.lock().unwrap().len(), models_before);
}

#[tokio::test]
async fn an_evaluation_without_a_pinned_sample_is_graded_post_hoc_and_kept_apart() {
    // Given: an evaluation started before its thread had a sample, and a sample made afterwards.
    let fixture = Fixture::new().await;
    let evaluation = run(
        fixture.args(None),
        fixture.deps(writes_notes(), vec![decision("finish", "")]),
        |_| {},
    )
    .await
    .unwrap();
    let handle = fixture.recorded.storage.handle();
    let grade = |database: Option<PathBuf>| {
        let dir = output::PinnedDir::open_path(&evaluation.dir).unwrap();
        async move { crate::report::checks_only_pinned(vec![dir], database.as_deref(), |_| {}).await }
    };

    // When: it is graded without a database to read the sample from, and with one.
    let without = grade(None).await.unwrap_err();
    handle.save_eval_sample(pinned_sample(&["late"])).unwrap();
    let first = grade(Some(fixture.recorded.config.db_path.clone()))
        .await
        .unwrap()
        .remove(0);
    handle.save_eval_sample(pinned_sample(&["later"])).unwrap();
    let second = grade(Some(fixture.recorded.config.db_path.clone()))
        .await
        .unwrap()
        .remove(0);

    // Then: it is refused without a sample, marked post-hoc with one, and a changed sample
    // leaves a separate result next to the earlier one.
    assert!(
        without.to_string().contains("no checks to grade"),
        "{without}"
    );
    assert_eq!(first.basis, crate::report::Basis::CurrentSample);
    assert!(first.note.contains("Post-hoc"), "{}", first.note);
    assert_ne!(first.sample_hash, second.sample_hash);
    assert!(evaluation.dir.join(first.file_name("json")).is_file());
    assert!(evaluation.dir.join(second.file_name("json")).is_file());
    let manifest = read_json(&evaluation.dir.join(output::MANIFEST_FILE));
    assert!(manifest.get("sample").is_none());
}

#[tokio::test]
async fn regrading_the_same_sample_keeps_the_earlier_result_and_writes_a_new_one() {
    // Given: a finished evaluation that pinned a sample, graded once.
    let fixture = Fixture::new().await;
    fixture
        .recorded
        .storage
        .handle()
        .save_eval_sample(pinned_sample(&[]))
        .unwrap();
    let evaluation = run(
        fixture.args(None),
        fixture.deps(writes_notes(), vec![decision("finish", "")]),
        |_| {},
    )
    .await
    .unwrap();
    let grade = || async {
        let dir = output::PinnedDir::open_path(&evaluation.dir).unwrap();
        crate::report::checks_only_pinned(vec![dir], None, |_| {})
            .await
            .unwrap()
            .remove(0)
    };
    let first = grade().await;
    let first_json = std::fs::read(evaluation.dir.join(first.file_name("json"))).unwrap();
    let first_md = std::fs::read(evaluation.dir.join(first.file_name("md"))).unwrap();

    // When: the same sample is graded again from the same evidence.
    let second = grade().await;

    // Then: the second analysis has its own numbered files, and the first result's files
    // are exactly as they were.
    assert_eq!(first.sample_hash, second.sample_hash);
    assert_eq!((first.analysis, second.analysis), (1, 2));
    assert_ne!(first.file_name("json"), second.file_name("json"));
    assert!(evaluation.dir.join(second.file_name("json")).is_file());
    assert!(evaluation.dir.join(second.file_name("md")).is_file());
    assert_eq!(
        std::fs::read(evaluation.dir.join(first.file_name("json"))).unwrap(),
        first_json
    );
    assert_eq!(
        std::fs::read(evaluation.dir.join(first.file_name("md"))).unwrap(),
        first_md
    );
}

fn with_common(fixture: &Fixture, mut args: EvalArgs, common: &str) -> EvalArgs {
    let path = fixture.user.path().join("common.toml");
    std::fs::write(&path, common).unwrap();
    args.common = Some(path);
    args
}

const WORKER_TEMPERATURE: &str = "[agents.worker.generation]\ntemperature = 0.2\n";

#[tokio::test]
async fn the_common_overlay_is_pinned_on_both_sides_and_the_manifest_records_what_changed() {
    // Given: a common overlay and a candidate that changes the worker's generation.
    let fixture = Fixture::new().await;
    let common = "[agents.reviewer.generation]\nmax_tokens = 4000\n";
    let args = with_common(&fixture, fixture.args(Some(WORKER_TEMPERATURE)), common);
    let deps = fixture.deps(vec![text("done")], vec![decision("finish", "")]);

    // When: the evaluation runs.
    let evaluation = run(args, deps, |_| {}).await.unwrap();

    // Then: the manifest keeps the common overlay, records the change as a binding difference
    // with the roles it reaches, and pins hashes of both sides, where the baseline already
    // carries the common overlay.
    let manifest = read_json(&evaluation.dir.join(output::MANIFEST_FILE));
    assert_eq!(manifest["common_overlay"], common);
    assert_eq!(
        manifest["changes"]["bindings"],
        serde_json::json!(["worker"])
    );
    assert_eq!(
        manifest["changes"]["affected_roles"],
        serde_json::json!(["worker"])
    );
    assert_eq!(
        manifest["changes"]["tool_descriptions"],
        serde_json::json!([])
    );
    let user = Some(fixture.user.path());
    let project = fixture.recorded.source.root().canonicalize().unwrap();
    let candidate = Overlay {
        text: WORKER_TEMPERATURE.into(),
        value: toml::from_str(WORKER_TEMPERATURE).unwrap(),
        eval_candidate: None,
    };
    let common = Overlay {
        text: common.into(),
        value: toml::from_str(common).unwrap(),
        eval_candidate: None,
    };
    let sample = manifest["pins"]["inputs"]["sample_hash"]
        .as_str()
        .map(str::to_owned);
    let with = pins::collect(
        user,
        &project,
        sample.clone(),
        Some(&common),
        Some(&candidate),
    )
    .unwrap();
    let without = pins::collect(user, &project, sample, None, Some(&candidate)).unwrap();
    assert_eq!(manifest["pins"]["digest"], with.digest());
    assert_eq!(
        manifest["pins"]["inputs"]["baseline_config_hash"],
        with.baseline_config_hash
    );
    assert_ne!(with.baseline_config_hash, without.baseline_config_hash);
    assert_eq!(manifest["pins"]["build"]["package"], "eval");
    assert!(manifest["pins"]["configured_models"]["baseline"].is_array());
    assert!(manifest["pins"]["configured_models"]["candidate"].is_array());
    assert!(
        manifest["runs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|run| run["observed"].is_object()),
        "{manifest}"
    );
}

#[tokio::test]
async fn a_common_overlay_cannot_change_anything_but_models_and_roles() {
    // Given: a common overlay that tries to change the sandbox.
    let fixture = Fixture::new().await;
    let args = with_common(
        &fixture,
        fixture.args(Some(WORKER_TEMPERATURE)),
        "[sandbox]\nweb_tools_enabled = false\n",
    );
    let deps = fixture.deps(vec![], vec![]);

    // When: the evaluation is started.
    let error = run(args, deps, |_| panic!("no replay may start"))
        .await
        .unwrap_err();

    // Then: it is refused as a common overlay, before anything is written.
    assert!(matches!(error, EvalError::Common(_)), "{error}");
    assert!(
        error
            .to_string()
            .contains("cannot be set by a common overlay"),
        "{error}"
    );
    assert!(!fixture.user.path().join("out").exists());
}

#[tokio::test]
async fn a_candidate_that_changes_nothing_is_refused_before_any_replay() {
    // Given: a candidate equal to the baseline.
    let fixture = Fixture::new().await;
    let deps = fixture.deps(vec![], vec![]);

    // When: the evaluation is started.
    let error = run(fixture.args(Some("[agents.worker]\n")), deps, |_| {
        panic!("no replay may start")
    })
    .await
    .unwrap_err();

    // Then: the comparison is refused with its reason, with no output and no model built.
    assert!(
        matches!(&error, EvalError::Comparison(text) if text.contains("changes nothing")),
        "{error}"
    );
    assert!(!fixture.user.path().join("out").exists());
    assert!(fixture.agents.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_description_only_candidate_runs_and_each_replay_records_its_initial_context() {
    // Given: a user configuration whose worker uses gpt-4o of `primary`, and a candidate that
    // only rewrites the description of `read` for that model.
    let fixture = Fixture::new().await;
    preflight_config(&fixture, "http://127.0.0.1:1".into());
    let candidate = "[model_tool_descriptions.primary.gpt-4o]\nread = \"Read.\"\n";
    let deps = fixture.deps(vec![text("done")], vec![decision("finish", "")]);

    // When: the evaluation runs.
    let evaluation = run(fixture.args(Some(candidate)), deps, |_| {})
        .await
        .unwrap();

    // Then: it is accepted as a description change and not as a role swap, and every replay
    // left the initial system and tools its own runtime composed.
    let manifest = read_json(&evaluation.dir.join(output::MANIFEST_FILE));
    assert_eq!(manifest["swapped_roles"], serde_json::json!([]));
    assert_eq!(manifest["changes"]["bindings"], serde_json::json!([]));
    assert_eq!(manifest["changes"]["tool_descriptions"][0]["tool"], "read");
    for run in manifest["runs"].as_array().unwrap() {
        let dir = evaluation.dir.join(run["dir"].as_str().unwrap());
        let recorded: output::BaseContextSummary =
            serde_json::from_slice(&std::fs::read(dir.join(output::BASE_CONTEXT_FILE)).unwrap())
                .unwrap();
        assert!(
            recorded.tool_count > 0 && recorded.tools_tokens > 0,
            "{recorded:?}"
        );
        assert!(recorded.system_tokens > 0, "{recorded:?}");
    }
}

#[tokio::test]
async fn an_evaluation_pinned_to_other_inputs_runs_nothing() {
    // Given: a pinned digest of inputs that no longer match.
    let fixture = Fixture::new().await;
    let mut args = fixture.args(Some(WORKER_TEMPERATURE));
    args.approved_digest = Some("0".repeat(64));
    let deps = fixture.deps(vec![], vec![]);

    // When: the evaluation is started.
    let error = run(args, deps, |_| panic!("no replay may start"))
        .await
        .unwrap_err();

    // Then: it is refused, and nothing was written.
    assert!(
        matches!(&error, EvalError::Usage(text) if text.contains("changed after eval_start pinned them")),
        "{error}"
    );
    assert!(!fixture.user.path().join("out").exists());
    assert!(fixture.agents.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_preset_edited_after_the_baseline_stops_the_evaluation_before_the_candidate() {
    // Given: an evaluation of one baseline and one candidate replay.
    let fixture = Fixture::new().await;
    let deps = fixture.deps(vec![text("done")], vec![decision("finish", "")]);
    let presets = fixture.user.path().join("presets");

    // When: a prompt preset is edited as the baseline ends.
    let result = run(fixture.args(Some(WORKER_TEMPERATURE)), deps, |report| {
        if report.label == BASELINE {
            std::fs::create_dir_all(&presets).unwrap();
            std::fs::write(presets.join("role-worker.md"), "edited between the replays").unwrap();
        }
    })
    .await;

    // Then: the candidate never starts, and the manifest says the evaluation ended.
    let error = result.unwrap_err();
    assert!(
        matches!(&error, EvalError::Usage(text) if text.contains("prompt presets")),
        "{error}"
    );
    let manifest = read_json(&fixture.user.path().join("out").join(output::MANIFEST_FILE));
    assert_eq!(manifest["runs"].as_array().unwrap().len(), 1);
    assert!(manifest["finished_at"].is_string());
}

#[tokio::test]
async fn the_project_layer_is_read_from_the_rebuilt_start_not_the_live_checkout() {
    // Given: a role profile that routes the worker to another model, which the live checkout
    // selects after the thread's start was captured.
    let fixture = Fixture::new().await;
    let mut config = preflight_config(&fixture, "http://127.0.0.1:1".into());
    let mut late = config.role_profile_config(None).unwrap();
    late.routing.routes.get_mut("worker").unwrap()[0].model = Some("missing".into());
    config.role_profiles.insert("post_capture".into(), late);
    std::fs::write(
        fixture.user.path().join("config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    let live_root = fixture.recorded.source.root();
    std::fs::create_dir_all(live_root.join(".agents/evorch")).unwrap();
    std::fs::write(
        live_root.join(".agents/evorch/config.toml"),
        "role_profile = 'post_capture'\n",
    )
    .unwrap();
    let live = load_config(Some(fixture.user.path()), Some(&live_root), None).unwrap();
    assert_eq!(roles::role_models(&live, "worker")[0].model, "missing");
    let deps = fixture.deps(vec![text("done")], vec![decision("finish", "")]);

    // When: the evaluation runs.
    let evaluation = run(fixture.args(Some(WORKER_TEMPERATURE)), deps, |_| {})
        .await
        .unwrap();

    // Then: the pinned models and hashes are those of the start the replays rebuild, and
    // differ from what the live checkout would have given.
    let manifest = read_json(&evaluation.dir.join(output::MANIFEST_FILE));
    let pinned = &manifest["pins"]["configured_models"];
    assert_eq!(pinned["baseline"][0]["model"], "gpt-4o", "{pinned}");
    assert_eq!(pinned["candidate"][0]["model"], "gpt-4o", "{pinned}");
    let candidate = Overlay {
        text: WORKER_TEMPERATURE.into(),
        value: toml::from_str(WORKER_TEMPERATURE).unwrap(),
        eval_candidate: None,
    };
    let sample = manifest["pins"]["inputs"]["sample_hash"]
        .as_str()
        .map(str::to_owned);
    let from_live = pins::collect(
        Some(fixture.user.path()),
        &live_root,
        sample,
        None,
        Some(&candidate),
    )
    .unwrap();
    assert_ne!(
        manifest["pins"]["digest"].as_str().unwrap(),
        from_live.digest()
    );
}

#[test]
fn the_offered_tools_are_those_whose_description_the_models_edit_interface_sends() {
    use config::EditToolConfig::{ApplyPatch, Edit};

    // Given: the tools a run recorded as offered, which still list both edit interfaces'
    // tools, and an arm whose profile `p` uses each interface in turn.
    let catalog = BuiltinCatalog::for_evaluation().unwrap();
    let recorded = serde_json::json!(["read", "edit", "write", "apply_patch", "run_js"]);
    let arm = |edit_tool| {
        let mut config = Config::default();
        config.providers.insert(
            "p".into(),
            config::ProviderProfileConfig {
                provider_type: config::ProviderTypeConfig::OpenAi,
                edit_tool: Some(edit_tool),
                ..config::ProviderProfileConfig::default()
            },
        );
        config
    };
    let offered = |config: &Config, profile| {
        offered_tools(
            Some(&recorded),
            Some((config, &catalog)),
            profile,
            Some("m"),
        )
    };

    assert_eq!(
        offered(&arm(Edit), Some("p")).unwrap(),
        ["read", "edit", "write"]
    );
    assert_eq!(
        offered(&arm(ApplyPatch), Some("p")).unwrap(),
        ["read", "apply_patch"]
    );
    // Then: an unknown profile, no profile, no record or no arm says nothing.
    assert_eq!(offered(&arm(Edit), Some("other")), None);
    assert_eq!(offered(&arm(Edit), None), None);
    assert_eq!(
        offered_tools(None, Some((&arm(Edit), &catalog)), Some("p"), Some("m")),
        None
    );
    assert_eq!(
        offered_tools(Some(&recorded), None, Some("p"), Some("m")),
        None
    );
}

struct QuietHost;

impl crate::evaluator::EvaluatorHost for QuietHost {
    fn deliver_notice(&self, run_id: &str, _notice: &str) -> Result<String, String> {
        Ok(run_id.to_owned())
    }

    fn reload_config(&self) -> Result<(), String> {
        Ok(())
    }
}

async fn eval_report(
    fixture: &Fixture,
    args: serde_json::Value,
) -> (tools::ToolResult, serde_json::Value) {
    let tools = crate::evaluator::tools(crate::evaluator::EvaluatorContext {
        database: fixture.recorded.config.db_path.clone(),
        storage: fixture.recorded.storage.handle(),
        user_config_dir: fixture.user.path().to_path_buf(),
        catalog_dir: None,
        bus: Arc::new(EventBus::new(16)),
        host: Arc::new(QuietHost),
        cli: None,
    });
    let tool = tools
        .iter()
        .find(|tool| tool.name() == "eval_report")
        .expect("eval_report");
    let result = tool.execute(args).await.unwrap();
    let value = serde_json::from_str(&result.content).unwrap_or(serde_json::Value::Null);
    (result, value)
}

#[tokio::test]
async fn every_replay_leaves_its_own_final_report_and_shell_run_for_eval_report() {
    // Given: two baseline and two candidate replays whose agents each run one
    // shell command and end with a report of their own.
    let fixture = Fixture::new().await;
    let mut deps = fixture.deps(vec![], vec![decision("finish", "")]);
    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    deps.models = Some(FixedModels {
        agent: Arc::new(move |bus| {
            let number = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let model = ScriptedModel::new(vec![
                tool(
                    "shell",
                    serde_json::json!({"command": "printf '%s' STDOUT_$((1+1))"}),
                ),
                text(&format!("REPORT-{number} 結果")),
            ]);
            model.attach(bus);
            model
        }),
        simulator: Arc::new(|bus| {
            let model = ScriptedModel::new(vec![decision("finish", "")]);
            model.attach(bus);
            model
        }),
    });
    let mut args = fixture.args(Some("[agents.worker.generation]\ntemperature = 0.2\n"));
    args.repeat = Some(2);
    args.output = Some(fixture.user.path().join("eval").join("e2e"));

    // When: the evaluation runs and the conversations are then made unreadable.
    let evaluation = run(args, deps, |_| {}).await.unwrap();
    for report in &evaluation.runs {
        std::fs::remove_file(report.dir.join(output::CONVERSATION_FILE)).unwrap();
        assert!(report.dir.join(crate::replay_evidence::FILE).is_file());
    }
    assert!(!evaluation.dir.join(output::REPORT_JSON_FILE).exists());

    // Then: eval_report returns each run's own report, whichever arm and repeat.
    let mut texts = Vec::new();
    for (run, number) in [
        ("baseline-1", 0),
        ("baseline-2", 1),
        ("candidate-1", 2),
        ("candidate-2", 3),
    ] {
        let (result, value) =
            eval_report(&fixture, serde_json::json!({"dir": "e2e", "run": run})).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.len() <= crate::replay_evidence::RESPONSE_MAX_BYTES);
        assert_eq!(
            value["final_report"]["text"],
            format!("REPORT-{number} 結果")
        );
        assert_eq!(value["final_report"]["state"], "available");
        assert_eq!(value["final_report"]["truncated"], false);
        assert_eq!(value["shell"]["total_starts"], 1);
        let row = &value["shell"]["executions"][0];
        assert_eq!(row["command"], "printf '%s' STDOUT_$((1+1))");
        assert_eq!(
            (row["status"].as_str(), row["exit_code"].as_i64()),
            (Some("completed"), Some(0))
        );
        assert_eq!(row["poll_count"], 0);
        // Nothing of the conversation or of the command's output is stored.
        assert!(
            !result.content.contains("fix the bug"),
            "{}",
            result.content
        );
        assert!(!result.content.contains("STDOUT_2"), "{}", result.content);
        texts.push(value["final_report"]["text"].as_str().unwrap().to_owned());
    }
    texts.sort();
    texts.dedup();
    assert_eq!(texts.len(), 4);
    let (unknown, _) = eval_report(
        &fixture,
        serde_json::json!({"dir": "e2e", "run": "candidate-3"}),
    )
    .await;
    assert!(unknown.is_error, "{}", unknown.content);
}

#[tokio::test]
async fn a_replay_that_could_not_prepare_its_workspace_says_it_never_started() {
    // Given: a recorded start whose source repository is gone.
    let fixture = Fixture::new().await;
    std::fs::remove_dir_all(fixture.recorded.source.root().join(".git")).unwrap();
    let mut args = fixture.args(None);
    args.output = Some(fixture.user.path().join("eval").join("gone"));

    // When: the evaluation is attempted.
    let outcome = run(args, fixture.deps(vec![], vec![]), |_| {}).await;

    // Then: it is refused before any replay, naming the missing repository.
    let error = outcome.unwrap_err().to_string();
    assert!(error.contains("source repository"), "{error}");
}

#[tokio::test]
async fn the_database_is_closed_and_marked_before_the_verify_command_runs() {
    // Given: a replay whose verify command stops at a gate (two named pipes), so the trial
    // is between closing its database and writing its outcome for as long as the test likes.
    let fixture = Fixture::new().await;
    let signal = fixture.user.path().join("signal");
    let gate = fixture.user.path().join("gate");
    for pipe in [&signal, &gate] {
        assert!(
            std::process::Command::new("mkfifo")
                .arg(pipe)
                .status()
                .unwrap()
                .success()
        );
    }
    let mut args = fixture.args(None);
    args.verify = Some(format!(
        "echo up > '{}'; cat '{}' > /dev/null",
        signal.display(),
        gate.display()
    ));
    let trial = fixture.user.path().join("out/runs/baseline-1");
    let deps = fixture.deps(vec![text("nothing to do")], vec![decision("finish", "")]);

    // When: the verify command is known to be running.
    let evaluation = run(args, deps, |_| {});
    let observe = async {
        let read = signal.clone();
        tokio::task::spawn_blocking(move || std::fs::read_to_string(read))
            .await
            .unwrap()
            .unwrap();

        // Then: no outcome exists yet, the database is closed (no side file) and marked, and
        // it reads as a finished snapshot with the conversation in it.
        assert!(!trial.join(output::OUTCOME_FILE).exists());
        assert!(trial.join(output::DATABASE_CLOSED_FILE).exists());
        assert!(!trial.join("evorch.db-wal").exists());
        assert!(!trial.join("evorch.db-shm").exists());
        let database =
            storage::Database::open_read_only_immutable(&trial.join(output::DATABASE_FILE))
                .unwrap();
        assert!(!database.events_all_ordered().unwrap().is_empty());

        let release = gate.clone();
        tokio::task::spawn_blocking(move || std::fs::write(release, "go"))
            .await
            .unwrap()
            .unwrap();
    };
    let (result, ()) = tokio::join!(evaluation, observe);
    result.unwrap();

    // And: once the trial is done, its outcome is there and the marker stays.
    assert!(trial.join(output::OUTCOME_FILE).exists());
    assert!(trial.join(output::DATABASE_CLOSED_FILE).exists());
}

/// The provider at `base_url`, with the judge on a route and model of its own.
fn pinnable_config(fixture: &Fixture, base_url: String, models: [&str; 2], worker: &str) {
    let [agent, judge] = models;
    let text = format!(
        r#"version = 3

[providers.primary]
provider_type = "openai-compatible"
api_protocol = "openai-completions"
base_url = "{base_url}"
credential = {{ type = "env", var = "KEY" }}
default_model = "{agent}"
models = ["{agent}", "{judge}"]

[providers.spare]
provider_type = "openai-compatible"
base_url = "http://127.0.0.1:1/api-key/hunter2/v1?key=hunter2"
credential = {{ type = "env", var = "KEY" }}

[routing.routes]
worker = [{{ profile = "primary", model = "{agent}" }}]
reviewer = [{{ profile = "primary", model = "{agent}" }}]
orchestrator = [{{ profile = "primary", model = "{agent}" }}]
judge = [{{ profile = "primary", model = "{judge}" }}]

[eval.judge]
models = [{{ route = "judge" }}]
{worker}"#
    );
    std::fs::write(fixture.user.path().join("config.toml"), text).unwrap();
}

/// Pin the current configuration for `args`, as `eval_start` does.
fn pin(fixture: &Fixture, args: &mut EvalArgs) -> Box<pins::PinnedRun> {
    let dir = fixture.user.path();
    let text = std::fs::read_to_string(args.candidate.as_ref().unwrap()).unwrap();
    let candidate = Overlay {
        value: toml::from_str(&text).unwrap(),
        eval_candidate: None,
        text,
    };
    let user = load_config(Some(dir), None, None).unwrap();
    let side = load_config(Some(dir), None, Some(&candidate.value)).unwrap();
    let inputs =
        pins::collect_from(Some(dir), None, None, Some(&candidate), &user, Some(&side)).unwrap();
    let pinned =
        pins::PinnedRun::new("thread-1".into(), inputs, user.clone(), user, Some(side)).unwrap();
    args.approved_digest = Some(pinned.digest.clone());
    Box::new(pinned)
}

fn replay_script(model: &str) -> Vec<mock_openai::ScriptedResponse> {
    let finish = r#"{"action":"finish","text":"","reason":"done"}"#;
    ["baseline", "candidate"]
        .into_iter()
        .flat_map(|side| {
            [
                mock_openai::ScriptedResponse::text_stream(side, model, ["done"]),
                mock_openai::ScriptedResponse::text_stream(side, model, [finish]),
            ]
        })
        .collect()
}

fn judge_script(model: &str) -> Vec<mock_openai::ScriptedResponse> {
    let verdicts: serde_json::Map<String, serde_json::Value> = crate::judge::aspects(false)
        .into_iter()
        .map(|aspect| {
            (
                aspect.to_owned(),
                serde_json::json!({"winner": "tie", "reason": "alike"}),
            )
        })
        .collect();
    let verdicts = serde_json::Value::Object(verdicts).to_string();
    let analysis = serde_json::json!({
        "time_and_tokens": "a", "detours": "b", "delegation": "c",
        "affected_roles": "d", "difference": "e",
    })
    .to_string();
    [verdicts.clone(), verdicts, analysis]
        .into_iter()
        .map(|answer| mock_openai::ScriptedResponse::text_stream("judge", model, [answer]))
        .collect()
}

/// The inference requests a mock received, as (model, temperature).
fn inferences(mock: &mock_openai::StreamingMockOpenAi) -> Vec<(String, Option<f64>)> {
    mock.recorded_requests()
        .into_iter()
        .filter(|request| request.method == "POST")
        .map(|request| {
            (
                request.body["model"].as_str().unwrap().to_owned(),
                request.body["temperature"]
                    .as_f64()
                    .map(|value| (value * 10.0).round() / 10.0),
            )
        })
        .collect()
}

fn mock(
    responses: Vec<mock_openai::ScriptedResponse>,
    models: [&str; 2],
) -> mock_openai::StreamingMockOpenAi {
    mock_openai::StreamingMockOpenAi::spawn_with_prompt_cache_models(
        responses,
        models.map(str::to_owned).to_vec(),
    )
}

async fn judged(fixture: &Fixture, dir: &Path) -> crate::Report {
    try_judged(fixture, dir, false).await.unwrap()
}

async fn try_judged(
    fixture: &Fixture,
    dir: &Path,
    rejudge: bool,
) -> Result<crate::Report, EvalError> {
    let deps = crate::ReportDeps {
        env: Arc::new(routing::MapEnv::from_iter([("KEY", "fixture-secret")])),
        judge: None,
        credentials: Some(Arc::new(
            sandbox::credential::FileCredentialStore::open(fixture.user.path().join("credentials"))
                .unwrap(),
        )),
        catalog: None,
    };
    let args = crate::ReportArgs {
        dirs: vec![dir.to_path_buf()],
        user_config_dir: Some(fixture.user.path().into()),
        rejudge,
    };
    crate::report(args, &deps)
        .await
        .map(|mut reports| reports.remove(0))
}

#[tokio::test]
async fn a_pinned_evaluation_keeps_its_models_while_the_configuration_changes() {
    const PINNED: [&str; 2] = ["gpt-4o", "gpt-4o-judge"];
    const CHANGED: [&str; 2] = ["gpt-5", "gpt-5-judge"];
    let fixture = Fixture::new().await;
    let mut script = replay_script(PINNED[0]);
    script.extend(judge_script(PINNED[1]));
    let first = mock(script, PINNED);
    let second = mock(Vec::new(), CHANGED);
    let changed = "\n[agents.worker.generation]\ntemperature = 0.9\n";
    pinnable_config(&fixture, first.base_url(), PINNED, "");
    let deps = |pinned| {
        let mut deps = fixture.deps(vec![], vec![]);
        deps.models = None;
        deps.env = Arc::new(routing::MapEnv::from_iter([("KEY", "fixture-secret")]));
        deps.pinned = Some(pinned);
        deps
    };

    // Given: an evaluation pinned on the first provider. When: the configuration is
    // saved again, pointing everything elsewhere, as the baseline ends.
    let mut args = fixture.args(Some(WORKER_TEMPERATURE));
    let pinned = pin(&fixture, &mut args);
    let judge_digest = storage::eval_sample::sha256_hex(&pinned.judge_bytes);
    let evaluation = run(args, deps(pinned), |report| {
        if report.label == BASELINE {
            pinnable_config(&fixture, second.base_url(), CHANGED, changed);
        }
    })
    .await
    .unwrap();

    // Then: the candidate's agent and simulator requests still went to the pinned
    // provider and model, with the candidate's own temperature.
    for replay in &evaluation.runs {
        assert_eq!(
            replay.outcome.status,
            Status::Completed,
            "{:?}",
            replay.outcome
        );
    }
    let sent = inferences(&first);
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert!(sent.iter().all(|(model, _)| model == PINNED[0]), "{sent:?}");
    assert_eq!(sent[2], (PINNED[0].to_owned(), Some(0.2)), "{sent:?}");
    assert_eq!(inferences(&second), []);
    // And: the judge settings are kept, private, under the digest the manifest records.
    let kept = evaluation.dir.join(pins::judge::FILE);
    assert_eq!(
        storage::eval_sample::sha256_file_hex(&kept).unwrap(),
        judge_digest
    );
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&kept).unwrap().permissions())
            & 0o777,
        0o600
    );
    let manifest = read_json(&evaluation.dir.join(output::MANIFEST_FILE));
    assert_eq!(manifest["pins"]["judge_snapshot"], judge_digest.as_str());
    // And: no URL of any provider is in them.
    let text = std::fs::read_to_string(&kept).unwrap();
    for part in ["://", "127.0.0.1", "hunter2"] {
        assert!(!text.contains(part), "{part}: {text}");
    }

    // When / Then: the provider now has another URL, so a report and a rejudge are
    // refused by its name, before anything is written or asked.
    let refused = |result: Result<crate::Report, EvalError>| {
        let error = result.unwrap_err();
        assert!(
            matches!(&error, EvalError::Usage(text)
                if text.contains("`primary`") && !text.contains("`spare`") && !text.contains("://")),
            "{error}"
        );
    };
    for rejudge in [false, true] {
        refused(try_judged(&fixture, &evaluation.dir, rejudge).await);
    }
    assert!(!evaluation.dir.join(output::REPORT_JSON_FILE).exists());
    assert_eq!(inferences(&first).len(), 4);
    assert_eq!(inferences(&second), []);

    // When: the URL is the first one again, everything else still changed.
    pinnable_config(&fixture, first.base_url(), CHANGED, changed);
    let report = judged(&fixture, &evaluation.dir).await;

    // Then: the pinned judge judged it.
    assert!(report.pairs[0].judging_error.is_none(), "{report:?}");
    assert_eq!(report.judge.source, "eval.judge");
    let sent = inferences(&first);
    assert_eq!(sent.len(), 7, "{sent:?}");
    assert!(sent[4..].iter().all(|(model, _)| model == PINNED[1]));
    first.enqueue(judge_script(PINNED[1]));
    let report = try_judged(&fixture, &evaluation.dir, true).await.unwrap();
    assert!(report.pairs[0].judging_error.is_none(), "{report:?}");
    let sent = inferences(&first);
    assert_eq!(sent.len(), 10, "{sent:?}");
    assert!(sent[7..].iter().all(|(model, _)| model == PINNED[1]));
    assert_eq!(inferences(&second), []);

    // When / Then: the other URL again, which the cached judgments do not excuse.
    pinnable_config(&fixture, second.base_url(), CHANGED, changed);
    refused(try_judged(&fixture, &evaluation.dir, false).await);

    // When: a new evaluation is pinned after the change.
    second.enqueue(replay_script(CHANGED[0]));
    let mut args = fixture.args(Some(WORKER_TEMPERATURE));
    args.output = Some(fixture.user.path().join("out-after"));
    let pinned = pin(&fixture, &mut args);
    run(args, deps(pinned), |_| {}).await.unwrap();

    // Then: it runs on the new provider, model and settings.
    let sent = inferences(&second);
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert_eq!(sent[0], (CHANGED[0].to_owned(), Some(0.9)), "{sent:?}");
    assert_eq!(sent[2], (CHANGED[0].to_owned(), Some(0.2)), "{sent:?}");
    assert_eq!(inferences(&first).len(), 10);

    // When: the first evaluation's judge settings can no longer be read.
    second.enqueue(judge_script(CHANGED[1]));
    std::fs::write(&kept, "{}").unwrap();
    let report = judged(&fixture, &evaluation.dir).await;

    // Then: the current judge is asked, and the report says why.
    assert!(
        report
            .judge
            .source
            .contains("the pinned one could not be read: it is not the file"),
        "{}",
        report.judge.source
    );
    let sent = inferences(&second);
    assert_eq!(sent.len(), 7, "{sent:?}");
    assert!(sent[4..].iter().all(|(model, _)| model == CHANGED[1]));
    assert_eq!(inferences(&first).len(), 10);
}

#[tokio::test]
async fn a_pinned_evaluation_still_refuses_an_edited_preset_and_another_overlay() {
    // Given: a pinned evaluation of one baseline and one candidate replay.
    let fixture = Fixture::new().await;
    let presets = fixture.user.path().join("presets");
    let mut args = fixture.args(Some(WORKER_TEMPERATURE));
    let pinned = pin(&fixture, &mut args);
    let mut deps = fixture.deps(vec![text("done")], vec![decision("finish", "")]);
    deps.pinned = Some(pinned.clone());

    // When: a prompt preset is edited as the baseline ends.
    let error = run(args.clone(), deps, |report| {
        if report.label == BASELINE {
            std::fs::create_dir_all(&presets).unwrap();
            std::fs::write(presets.join("role-worker.md"), "edited between the replays").unwrap();
        }
    })
    .await
    .unwrap_err();

    // Then: the candidate never starts.
    assert!(
        matches!(&error, EvalError::Usage(text) if text.contains("prompt presets")),
        "{error}"
    );
    let manifest = read_json(&fixture.user.path().join("out").join(output::MANIFEST_FILE));
    assert_eq!(manifest["runs"].as_array().unwrap().len(), 1);

    // When: the pinned configuration is offered to another overlay.
    std::fs::remove_dir_all(&presets).unwrap();
    std::fs::write(
        args.candidate.as_ref().unwrap(),
        "[agents.worker.generation]\n",
    )
    .unwrap();
    args.output = Some(fixture.user.path().join("out-other"));
    let mut deps = fixture.deps(vec![], vec![]);
    deps.pinned = Some(pinned);
    let error = run(args, deps, |_| panic!("no replay may start"))
        .await
        .unwrap_err();

    // Then: nothing is made.
    assert!(
        matches!(&error, EvalError::Usage(text) if text.contains("changed after eval_start pinned them")),
        "{error}"
    );
    assert!(!fixture.user.path().join("out-other").exists());
}

#[tokio::test]
async fn without_a_pinned_configuration_only_the_digest_of_the_current_inputs_runs() {
    // Given: a run that carries an approval, in a process that holds no
    // configuration for it.
    let fixture = Fixture::new().await;
    let mut args = fixture.args(Some(WORKER_TEMPERATURE));
    let pinned = pin(&fixture, &mut args);

    // When: the approval is the one of a pinned configuration.
    let error = run(args.clone(), fixture.deps(vec![], vec![]), |_| {
        panic!("no replay may start")
    })
    .await
    .unwrap_err();

    // Then: it is refused: only the process that pinned it can honour it.
    assert!(
        matches!(&error, EvalError::Usage(text) if text.contains("Run eval_start again")),
        "{error}"
    );
    assert!(!fixture.user.path().join("out").exists());

    // When: the approval is the digest of the inputs, as earlier builds pinned it.
    args.approved_digest = Some(pinned.inputs.digest());
    let evaluation = run(
        args,
        fixture.deps(vec![text("done")], vec![decision("finish", "")]),
        |_| {},
    )
    .await
    .unwrap();

    // Then: it runs, and keeps no judge for its reports.
    assert_eq!(evaluation.runs.len(), 2);
    assert!(!evaluation.dir.join(pins::judge::FILE).exists());
    let manifest = read_json(&evaluation.dir.join(output::MANIFEST_FILE));
    assert!(manifest["pins"].get("judge_snapshot").is_none());
}
