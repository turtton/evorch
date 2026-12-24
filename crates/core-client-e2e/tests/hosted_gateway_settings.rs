//! OpenCode Go and Neuralwatt saved under a name of the person's own choosing, through
//! the production core composition (`BootstrappedHost`, real `SettingsArea`, real config
//! file and real project model), reach the model picker with their own kind, the model
//! that was added, and a quota switch that stays off when the settings are read again.
//!
//! Nothing here contacts a provider: the saved provider points at a closed loopback
//! port, the project model is only composed (never asked), and no quota is read because
//! no client asks for it. Every wait observes an event of the core.
use async_trait::async_trait;
use gui::model::model_picker::{PickerRow, ProfileSummary, picker_rows};
use std::sync::Arc;
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_protocol::{
    commands::{Command, CommandResult},
    envelope::{ReplyEnvelope, ReplyPayload, ReplyResult, RequestBody, RequestEnvelope},
    events::{Subscribe, SubscriptionScope, UiEvent},
    ids::{OperationId, ProjectId, RequestId, SessionId},
    namespaces::settings::*,
    operation::OperationState,
    queries::{Query, QueryReply},
};

/// The one process-wide variable the saved providers name. Real value never leaves the
/// process, and no request is made with it.
const KEY_ENV: &str = "EVORCH_E2E_GATEWAY_SETTINGS_KEY";

struct Idle;
#[async_trait]
impl runtime::AgentModel for Idle {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        std::future::pending().await
    }
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "gateway-settings".into()
    }
}

struct Unisolated;
impl runtime::SandboxFactory for Unisolated {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        _: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

async fn ask(http: &reqwest::Client, root: &str, id: &str, body: RequestBody) -> ReplyEnvelope {
    http.post(format!("{root}/api/v1/request"))
        .header("Origin", root)
        .json(&RequestEnvelope {
            request_id: RequestId::new(id).unwrap(),
            session_id: SessionId::new("gateway-settings").unwrap(),
            body,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

fn query(reply: ReplyEnvelope) -> SettingsReply {
    match reply.result {
        ReplyResult::Success(ReplyPayload::Query(QueryReply::Settings(reply))) => reply,
        other => panic!("{other:?}"),
    }
}

fn snapshot(reply: ReplyEnvelope) -> SettingsSnapshot {
    match query(reply) {
        SettingsReply::Settings(snapshot) => *snapshot,
        other => panic!("{other:?}"),
    }
}

fn accepted(reply: ReplyEnvelope) -> OperationId {
    match reply.result {
        ReplyResult::Success(ReplyPayload::Command(reply)) => match reply.result.map(|b| *b) {
            Some(CommandResult::Settings(SettingsResult::Operation(view))) => {
                view.operation.operation_id
            }
            other => panic!("{other:?}"),
        },
        other => panic!("the command was not accepted: {other:?}"),
    }
}

async fn ended(
    events: &mut workbench_host::subscriptions::Subscription,
    id: &OperationId,
) -> OperationState {
    loop {
        let envelope = events.recv().await.expect("the subscription is open");
        if let UiEvent::Settings(SettingsEvent::SettingsOperationCompleted { operation }) =
            envelope.event
            && &operation.operation.operation_id == id
        {
            return operation.operation.state;
        }
    }
}

fn model(id: &str) -> ModelInput {
    ModelInput {
        id: id.into(),
        enabled: true,
        kind: None,
        context_override: None,
    }
}

// Given: a real core with a project, and OpenCode Go and Neuralwatt saved under aliases with
//        a model added beyond the default, a credential from an environment variable and
//        the quota switch off
// When: the settings are read again and the project's model choices are asked for over the
//       wire, and the picker lists them
// Then: each alias keeps its dedicated kind, its models, its credential reference and its
//       quota switch, and the picker offers the alias under the kind's name with the added
//       model among its rows
#[tokio::test(flavor = "multi_thread")]
async fn saved_gateways_reach_the_picker_with_their_kind_and_keep_the_quota_switch_off() {
    // SAFETY: Category 13 — library contract. This dedicated test binary has one test, so no
    // other thread reads or writes KEY_ENV while the host composes the project's model.
    unsafe { std::env::set_var(KEY_ENV, "fixture-gateway-key") };

    let dir = test_socket_dir::SplitDir::new();
    let root = dir.path().canonicalize().unwrap();
    // The project whose model is composed from the saved file (the startup project keeps
    // the test's fixed model), registered the way the sidebar file registers one.
    let project_root = root.join("project");
    std::fs::create_dir(&project_root).unwrap();
    let mut document = workspace_state::SidebarDocument::default();
    document
        .sidebar
        .add_project(
            workspace_state::ProjectId::new("gateways"),
            "gateways",
            &project_root,
        )
        .unwrap();
    let store = workspace_state::SidebarStore::new(root.join("sidebar.json"));
    let lock = store.lock().unwrap();
    store.write(&lock, &document).unwrap();
    drop(lock);
    std::fs::write(root.join("config.toml"), "version = 3\n").unwrap();

    let mut boot = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: root.clone(),
            project_root: root.clone(),
            ownership_root: dir.sockets().to_path_buf(),
        },
        TestSeams {
            model: Arc::new(Idle),
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap();
    let mut events = boot
        .host
        .lock()
        .unwrap()
        .projection()
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .unwrap();
    let identity = core_instance::ConfigIdentity::new(&root.join("identity")).unwrap();
    let instance = evorch_core::instance::Instance::acquire(
        &core_instance::LaunchGuard::acquire(&identity).unwrap(),
        dir.sockets(),
    )
    .unwrap();
    let backend = Arc::new(evorch_core::backend::HostBackend::new(
        boot.host.clone(),
        instance.identity.clone(),
    ));
    let web = workbench_web::WebServer::start(
        workbench_web::WebServerConfig {
            enabled: true,
            bind: ([127, 0, 0, 1], 0).into(),
            ..Default::default()
        },
        backend,
    )
    .await
    .unwrap()
    .unwrap();
    let url = format!("http://{}", web.local_addr());
    let http = reqwest::Client::new();

    let gateways = [
        (
            OpenaiCompatibleKind::OpencodeGo,
            ProviderKind::OpencodeGo,
            "team-go",
            "kimi-k3",
            "opencode-go",
        ),
        (
            OpenaiCompatibleKind::Neuralwatt,
            ProviderKind::Neuralwatt,
            "team-nw",
            "nw-small",
            "neuralwatt",
        ),
    ];
    for (n, (input_kind, _, alias, default, _)) in gateways.into_iter().enumerate() {
        let current = snapshot(
            ask(
                &http,
                &url,
                &format!("snapshot-{n}"),
                RequestBody::Query(Query::Settings(SettingsQuery::GetSettingsSnapshot {})),
            )
            .await,
        );
        let id = OperationId::new(format!("save-{alias}")).unwrap();
        let saved = ask(
            &http,
            &url,
            &format!("save-{n}"),
            RequestBody::Command(Command::Settings(SettingsCommand::SaveProvider(Box::new(
                SaveProvider {
                    sign_in: None,
                    api_key: None,
                    operation_id: id.clone(),
                    expected_revision: current.revision,
                    original_name: None,
                    provider: ProviderInput::OpenaiCompatible {
                        name: alias.into(),
                        kind: input_kind,
                        base_url: "http://127.0.0.1:9/v1".into(),
                        credential: CredentialRef::Env {
                            var: KEY_ENV.into(),
                        },
                        models: vec![model(default), model("added-from-the-list")],
                        excluded_models: vec![],
                        default_model: default.into(),
                        show_quota: Some(false),
                        max_concurrent_requests: None,
                        stop_at_quota_used_percent: None,
                        stop_below_balance_usd: None,
                        management_credential: None,
                        supports_fast: false,
                    },
                    management_key: None,
                },
            )))),
        )
        .await;
        assert_eq!(accepted(saved), id);
        assert_eq!(ended(&mut events, &id).await, OperationState::Ready);
    }

    // Asked again, the settings still describe each alias by its kind and keep the switch off.
    let reread = snapshot(
        ask(
            &http,
            &url,
            "reread",
            RequestBody::Query(Query::Settings(SettingsQuery::GetSettingsSnapshot {})),
        )
        .await,
    );
    for (_, view_kind, alias, default, _) in gateways {
        let view = reread
            .providers
            .iter()
            .find(|view| view.name == alias)
            .unwrap_or_else(|| panic!("{alias} is listed"));
        assert_eq!(view.kind, view_kind, "{alias}");
        assert!(view.quota_supported, "{alias}");
        assert!(!view.show_quota, "{alias}: the quota switch stays off");
        assert_eq!(view.default_model, default, "{alias}");
        assert_eq!(
            view.credential,
            CredentialRef::Env {
                var: KEY_ENV.into()
            },
            "{alias}"
        );
        assert_eq!(
            view.models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            [default, "added-from-the-list"],
            "{alias}"
        );
    }
    let wire = serde_json::to_value(&reread.providers).unwrap();
    let kinds: Vec<_> = wire
        .as_array()
        .unwrap()
        .iter()
        .map(|view| view["kind"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(kinds, ["opencode_go", "neuralwatt"], "the wire names");

    // The core's own mapping of the applied project model, as the picker receives it.
    let choices = match query(
        ask(
            &http,
            &url,
            "choices",
            RequestBody::Query(Query::Settings(SettingsQuery::ModelChoices {
                project: ProjectId::new("gateways").unwrap(),
            })),
        )
        .await,
    ) {
        SettingsReply::ModelChoices(choices) => choices,
        other => panic!("{other:?}"),
    };
    let summaries: Vec<ProfileSummary> = choices
        .profiles
        .iter()
        .map(|profile| ProfileSummary {
            name: profile.name.clone(),
            provider_type: profile.provider_type,
            models: profile.models.clone(),
            default_model: profile.default_model.clone(),
            effort_levels: profile.effort_levels.clone(),
            attributes: profile.attributes,
            details: Default::default(),
        })
        .collect();
    for (_, view_kind, alias, default, label) in gateways {
        let profile = summaries
            .iter()
            .find(|profile| profile.name == alias)
            .unwrap_or_else(|| panic!("{alias} is offered: {summaries:?}"));
        assert_eq!(profile.provider_type, view_kind, "{alias}");
        assert_eq!(profile.models, [default, "added-from-the-list"], "{alias}");
        assert_eq!(profile.default_model.as_deref(), Some(default), "{alias}");
        let rows = picker_rows(&summaries, label);
        for model in [default, "added-from-the-list"] {
            assert!(
                rows.iter().any(|row| matches!(row, PickerRow::Model(option)
                    if option.provider == label
                        && option.preference.profile == alias
                        && option.preference.model.as_deref() == Some(model))),
                "{alias}: the picker lists {model} under {label}: {rows:?}"
            );
        }
    }

    drop(web);
    boot.shutdown().await.unwrap();
    // SAFETY: Category 13 — library contract. Same single-test binary; the host is shut down.
    unsafe { std::env::remove_var(KEY_ENV) };
}
